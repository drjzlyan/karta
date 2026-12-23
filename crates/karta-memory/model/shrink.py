# int8 rows; each row's scale goes into the "weights" tensor model2vec reads.
import struct,json,sys,array
src,dst=sys.argv[1:3]
b=open(src,'rb').read(); n=struct.unpack('<Q',b[:8])[0]; h=json.loads(b[8:8+n])['embeddings']
rows,dim=h['shape']; a=array.array('f'); a.frombytes(b[8+n:])
q=array.array('b'); w=array.array('f')
for r in range(rows):
    v=a[r*dim:(r+1)*dim]; m=max(abs(x) for x in v)/127 or 1.0
    w.append(m); q.extend(max(-127,min(127,round(x/m))) for x in v)
e=rows*dim
hd=json.dumps({"weights":{"dtype":"F32","shape":[rows],"data_offsets":[0,rows*4]},"embeddings":{"dtype":"I8","shape":[rows,dim],"data_offsets":[rows*4,rows*4+e]}}).encode()
hd+=b' '*(-len(hd)%8)
open(dst,'wb').write(struct.pack('<Q',len(hd))+hd+w.tobytes()+q.tobytes())
